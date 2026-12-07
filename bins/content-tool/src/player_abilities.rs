// SPDX-License-Identifier: AGPL-3.0-or-later
//! `player-abilities`: builds the player ability table (`combat/player-abilities.json`, read by
//! `nw_content::player_abilities`) from the game paks and the content bundle (abilities design
//! note, 2026-10-31).
//!
//! Each ability list of the player grid with `WeaponRequirements` goes with the first weapon
//! stance (by `MannequinTag` cell) whose items have one of those item classes. The table keeps
//! every action of the list, each entry of each fragment they play that the weapon's tag states
//! can pick ([`possible_tags`]; its tags, length, `CAGE-Named` markers, transitions and hit, as a
//! basic attack's, [`crate::player_attacks`]), the
//! `Cooldowns_Player` times and `ManaCosts_Player` costs the actions name, and the `SpellData`
//! row of each cast.

#[cfg(test)]
use std::collections::BTreeSet;
use std::collections::{BTreeMap, HashMap};

use nw_content::generated::{SpellData, Tables};
use nw_content::player_abilities::{
    AbilityCast, AbilityList, ClipCast, FragmentMarker, FragmentRow, FragmentTransition, HEARTGEM_CLASS,
    ListAction, PlayerAbilities, SpellProjectile, SpellRow, TransitionTo,
};
use nw_content::player_attacks::stance_tags;
use nw_formats::input_profile::input_actions;
use nw_formats::mannequin::{
    ActionList, Condition, Fragment, GridList, ProcClip, TagChange, TagDefinition, TagGroup,
};

use crate::melee_shapes::{WeaponBody, ends_in_loop, ms};
use crate::player_attacks::{
    AnimationSources, BundleRows, CAST_CLIP, ClipPlay, NAMED_CLIP, NAMED_CLIP_NAME, NO_HIT_CLIP,
    NO_PROJECTILE_SPELL, SPELL_NAME, WeaponStance, fragment_attack, weapon_body,
};

/// Milliseconds per second.
const MS_PER_S: u64 = 1_000;
/// The client's input profile: the actions of every input number.
const INPUT_PROFILE: &str = "libs/config/defaultprofile.xml";
/// The clip that moves a running action on to another, and its parameters.
const TRANSITION_CLIP: &str = "CAGE-TransitionInstant";
/// The clip that keeps a press for the instant clip after it on its layer.
const BUFFERED_TRANSITION_CLIP: &str = "CAGE-TransitionBuffered";
const TRANSITION_ACTION: &str = "NewAction";
const TRANSITION_FRAGMENT: &str = "NewFragment";
const TRANSITION_INPUT: &str = "Input";
const TRANSITION_CONDITION: &str = "Condition";
/// The input profile's input that is always on: a transition that names it needs no input.
const ALWAYS_ON_INPUT: &str = "Test_AlwaysTrue";
/// The player grid's heart rune ability list (`playerdata/cage/`).
const RUNE_LIST_FILE: &str = "playeractions_ability_runes.actionlist";

/// What the build made and left out.
#[derive(Debug, Default)]
pub struct PlayerAbilitiesReport {
    /// Ability lists written.
    pub lists: usize,
    /// Actions written.
    pub actions: usize,
    /// Input action names written.
    pub inputs: usize,
    /// Each list or part left out, and why.
    pub skipped: Vec<(String, String)>,
}

/// The rows of the data tables an ability list reads.
struct AbilityRows<'a> {
    /// `Cooldowns_Player` time, ms, by lowercase ability id.
    cooldowns: HashMap<String, (String, u64)>,
    /// `ManaCosts_Player` cost by lowercase cost id.
    mana: HashMap<String, (String, f32)>,
    /// `SpellData` rows by lowercase spell id.
    spells: HashMap<String, &'a SpellData>,
}

impl<'a> AbilityRows<'a> {
    fn of(tables: &'a Tables) -> Self {
        Self {
            cooldowns: tables
                .cooldown_data
                .iter()
                .flat_map(|table| &table.rows)
                .map(|row| {
                    (
                        row.ability_id.to_lowercase(),
                        (
                            row.ability_id.clone(),
                            u64::try_from(row.time).unwrap_or_default() * MS_PER_S,
                        ),
                    )
                })
                .collect(),
            mana: tables
                .mana_data
                .iter()
                .flat_map(|table| &table.rows)
                // A mana cost is a small number.
                .map(|row| {
                    (
                        row.cost_id.to_lowercase(),
                        (row.cost_id.clone(), row.mana_cost as f32),
                    )
                })
                .collect(),
            spells: tables
                .spell_data
                .iter()
                .flat_map(|table| &table.rows)
                .map(|row| (row.spell_id.to_lowercase(), row))
                .collect(),
        }
    }

    fn mana_of(&self, cost: &str) -> Option<f32> {
        self.mana.get(&cost.to_lowercase()).map(|(_, cost)| *cost)
    }

    /// The spell row `id`, with its projectile from `sources` and its secondary spell (when
    /// `with_secondary`); a ranged spell without its ranged attack or flight, and a secondary
    /// spell without a row, go into `skipped`.
    fn spell(
        &self,
        id: &str,
        sources: &AnimationSources,
        skipped: &mut Vec<(String, String)>,
        with_secondary: bool,
    ) -> Option<SpellRow> {
        let row = self.spells.get(&id.to_lowercase())?;
        let secondary = row
            .secondary_spell_id
            .as_deref()
            .filter(|secondary| with_secondary && !secondary.is_empty())
            .and_then(|secondary| {
                let spell = self.spell(secondary, sources, skipped, false);
                if spell.is_none() {
                    skipped.push((
                        row.spell_id.clone(),
                        format!("secondary spell {secondary}: no row"),
                    ));
                }
                spell
            });
        let projectile = match (&row.ranged_attack_profile, &row.ranged_attack_name) {
            (Some(profile), Some(name)) => {
                let projectile = spell_projectile(sources, profile, name, row);
                if projectile.is_none() {
                    skipped.push((
                        row.spell_id.clone(),
                        format!("no ranged attack {profile}/{name} or no flight"),
                    ));
                }
                projectile
            }
            _ => None,
        };
        Some(SpellRow::of_data(
            row,
            row.mana_cost.as_deref().and_then(|cost| self.mana_of(cost)),
            projectile,
            secondary,
        ))
    }
}

/// The projectile of the spell `row`: its ranged attack `profile` / `name` and its prefab's
/// flight (none for a hit scan).
fn spell_projectile(
    sources: &AnimationSources,
    profile: &str,
    name: &str,
    row: &SpellData,
) -> Option<SpellProjectile> {
    let (range_m, radius_m, hit_scan) =
        *sources.ranged.get(&(profile.to_owned(), name.to_owned()))?;
    let flight = if hit_scan {
        None
    } else {
        let prefab = row.spell_prefab_path.as_deref()?.to_lowercase();
        Some(*sources.flights.get(&prefab)?)
    };
    Some(SpellProjectile {
        range_m,
        radius_m,
        flight,
    })
}

/// The weapon stance of the item classes `classes` (any case): the first whose `MannequinTag`
/// cell names one of them (`1H_Melee,Sword` for `Sword`), else the first whose items have one
/// (`2HAxe` items are `2H_Melee,GreatAxe`). The tag comes first because tools carry weapon
/// classes too (the fleshing knife items are of class `Sword`, Observed in the bundle).
fn stance_of<'a>(rows: &'a BundleRows, classes: &[String]) -> Option<&'a String> {
    let wanted = |class: &str| {
        classes
            .iter()
            .any(|wanted| wanted.eq_ignore_ascii_case(class))
    };
    rows.weapon_classes
        .keys()
        .find(|cell| stance_tags(cell).iter().any(|tag| wanted(tag)))
        .or_else(|| {
            rows.weapon_classes
                .iter()
                .find(|(_, own)| own.iter().any(|class| wanted(class)))
                .map(|(cell, _)| cell)
        })
}

/// The `CAGE-Named` markers of `fragments`, by start; a marker that is the last clip of its
/// layer has no end ([`FragmentMarker::end_ms`]).
fn markers_of(fragments: &[&Fragment]) -> Vec<FragmentMarker> {
    let mut markers: Vec<FragmentMarker> = fragments
        .iter()
        .flat_map(|fragment| fragment.clips_of(NAMED_CLIP))
        .filter_map(|clip| {
            Some(FragmentMarker {
                name: clip.param(NAMED_CLIP_NAME)?.to_owned(),
                start_ms: ms(clip.start_s),
                end_ms: clip.end_s.map(ms),
            })
        })
        .collect();
    markers.sort_by_key(|marker| marker.start_ms);
    markers
}

/// The `CAGE-TransitionInstant` clips of `fragments`, by start: each leads to an action of `list`
/// (`NewAction`, else the action that plays its `NewFragment`: the ice gauntlet's Ice Storm intro
/// goes on to `Ability_IceMagic_IceStorm_Aim`, the fragment of `IceMagic_IceStorm_AimSubState`),
/// or to a `NewFragment` that no action plays ([`TransitionTo::Fragment`]); a
/// clip that is the last of its layer has no end ([`FragmentTransition::end_ms`]). A clip's named condition is the one of `list`, else of
/// another of the action lists `all` (the bow's aim fragment tests the archery list's); a name
/// that none has stays a test that never holds. The buffer of a clip is the
/// `CAGE-TransitionBuffered` clip of its layer that starts last before it with the same
/// `NewAction` and `NewFragment`.
fn transitions_of(
    fragments: &[&Fragment],
    list: &ActionList,
    all: &[ActionList],
) -> Vec<FragmentTransition> {
    let mut transitions: Vec<FragmentTransition> = fragments
        .iter()
        .flat_map(|fragment| {
            fragment
                .clips_of(TRANSITION_CLIP)
                .map(move |clip| (clip, buffer_start_of(fragment, clip)))
        })
        .filter_map(|(clip, buffer_start_ms)| {
            let named = |key| clip.param(key).filter(|value| !value.is_empty());
            let to = named(TRANSITION_ACTION)
                .map(|action| TransitionTo::Action(action.to_owned()))
                .or_else(|| {
                    let fragment = named(TRANSITION_FRAGMENT)?;
                    Some(
                        list.actions
                            .iter()
                            .find(|action| action.fragment.eq_ignore_ascii_case(fragment))
                            .map_or_else(
                                || TransitionTo::Fragment(fragment.to_owned()),
                                |action| TransitionTo::Action(action.name.clone()),
                            ),
                    )
                })?;
            Some(FragmentTransition {
                to,
                input: clip
                    .param(TRANSITION_INPUT)
                    .filter(|input| !input.is_empty() && *input != ALWAYS_ON_INPUT)
                    .map(str::to_owned),
                condition: named(TRANSITION_CONDITION).map(|name| {
                    list.resolved_condition(name)
                        .or_else(|| all.iter().find_map(|other| other.resolved_condition(name)))
                        .unwrap_or_else(|| Condition::External(name.to_owned()))
                }),
                start_ms: ms(clip.start_s),
                end_ms: clip.end_s.map(ms),
                buffer_start_ms,
            })
        })
        .collect();
    transitions.sort_by_key(|transition| transition.start_ms);
    transitions
}

/// The start (ms) of the `CAGE-TransitionBuffered` clip of `fragment` that keeps a press for the
/// instant clip `instant`: on its layer, to the same place, the last that starts before it.
fn buffer_start_of(fragment: &Fragment, instant: &ProcClip) -> Option<u64> {
    let place = |clip: &ProcClip| {
        (
            clip.param(TRANSITION_ACTION).unwrap_or_default().to_owned(),
            clip.param(TRANSITION_FRAGMENT)
                .unwrap_or_default()
                .to_owned(),
        )
    };
    fragment
        .clips_of(BUFFERED_TRANSITION_CLIP)
        .filter(|buffered| {
            buffered.layer == instant.layer
                && buffered.start_s < instant.start_s
                && place(buffered) == place(instant)
        })
        .map(|buffered| ms(buffered.start_s))
        .max()
}

/// The Mannequin tags that an action of `list` sets: as it starts, as it stops or in a branch
/// (an `OnEnter` or `OnExit` of `Set`, in its default or a named case). A fragment entry that
/// needs a tag no stance and no action of the weapon's lists gives never plays for the weapon.
fn tags_set_in(list: &ActionList) -> Vec<String> {
    let mut tags: Vec<String> = list
        .actions
        .iter()
        .flat_map(|action| &action.tag_activities)
        .flat_map(|activity| {
            activity
                .default
                .iter()
                .chain(activity.cases.iter().map(|(_, case)| case))
        })
        .filter(|case| case.on_enter == TagChange::Set || case.on_exit == TagChange::Set)
        .map(|case| case.tag.clone())
        .collect();
    tags.sort();
    tags.dedup();
    tags
}

/// The tag sets of the entries of fragment `name` (any case) of the player databases that a
/// character whose tags are among `possible` can play, each once, in database and file order:
/// the entries without fragment tags whose every tag is in `possible` (any case).
fn entry_tags_of(sources: &AnimationSources, name: &str, possible: &[String]) -> Vec<Vec<String>> {
    let has = |tag: &String| possible.iter().any(|own| own.eq_ignore_ascii_case(tag));
    let mut found: Vec<Vec<String>> = Vec::new();
    for entry in sources
        .player
        .iter()
        .flat_map(|adb| &adb.fragments)
        .filter(|entry| entry.name.eq_ignore_ascii_case(name) && entry.frag_tags.is_empty())
        .filter(|entry| entry.tags.iter().all(has))
    {
        let same = |own: &Vec<String>| {
            own.len() == entry.tags.len()
                && own.iter().all(|tag| {
                    entry
                        .tags
                        .iter()
                        .any(|other| other.eq_ignore_ascii_case(tag))
                })
        };
        if !found.iter().any(same) {
            found.push(entry.tags.clone());
        }
    }
    found
}

/// The tags a character can hold while the lists of the grid list `list` run: the stance tags
/// of every weapon stance whose tags or items name one of its weapon classes (the bow's `Bow` and
/// `Bow,LongBow`: Observed, `WeaponItemDefinitions` of build 25810808 gives `Bow,LongBow` to the
/// player bows `BowT1` to `BowT5` and `Bow` to the tutorial and mob bows), and the tags that an
/// action of a grid list on for one of those classes sets ([`tags_set_in`]: the lists of a weapon
/// run as one).
fn possible_tags(sources: &AnimationSources, rows: &BundleRows, list: &GridList) -> Vec<String> {
    let names = |class: &String| {
        list.weapon_classes
            .iter()
            .any(|own| own.eq_ignore_ascii_case(class))
    };
    let mut tags: Vec<String> = rows
        .weapon_classes
        .iter()
        .filter(|(cell, classes)| stance_tags(cell).iter().any(names) || classes.iter().any(names))
        .flat_map(|(cell, _)| stance_tags(cell))
        .collect();
    let own_path = list.pak_path();
    for path in sources
        .grid
        .iter()
        .filter(|grid| grid.weapon_classes.iter().any(names))
        .map(GridList::pak_path)
        .chain(std::iter::once(own_path))
    {
        if let Some(index) = sources.action_paths.iter().position(|own| *own == path) {
            tags.extend(tags_set_in(&sources.actions[index]));
        }
    }
    tags.sort();
    tags.dedup();
    tags
}

/// The cooldown and mana cost ids `condition` tests, into `cooldowns` and `costs`.
fn tested_ids(condition: &Condition, cooldowns: &mut Vec<String>, costs: &mut Vec<String>) {
    match condition {
        Condition::All(parts) | Condition::Any(parts) => {
            for part in parts {
                tested_ids(part, cooldowns, costs);
            }
        }
        Condition::Not(part) => tested_ids(part, cooldowns, costs),
        Condition::Cooldown(id) => cooldowns.push(id.clone()),
        Condition::ManaCost { cost, .. } => costs.push(cost.clone()),
        _ => {}
    }
}

/// The row of the entry of fragment `fragment_name` for the tag state `entry` (the entry's own
/// tags), which action `action_name` of `action_list` plays with the weapon stance `weapon` and
/// its `body`: its player and attach database entries for those tags, length, scopes, markers,
/// transitions and hit. `None` when neither database has an entry for them.
fn fragment_row(
    (sources, rows, data, action_list): (
        &AnimationSources,
        &BundleRows,
        &AbilityRows<'_>,
        &ActionList,
    ),
    (weapon, body): (
        Option<&WeaponStance>,
        Option<&Result<Option<WeaponBody<'_>>, String>>,
    ),
    action_name: &str,
    fragment_name: &str,
    entry: &[&str],
    skipped: &mut Vec<(String, String)>,
) -> Option<FragmentRow> {
    let player = sources.player_fragment_any_case(fragment_name, entry);
    let attach = weapon
        .and_then(|weapon| weapon.attach.as_ref())
        .and_then(|path| sources.attach.get(path))
        .and_then(|adb| {
            let found = adb
                .fragments
                .iter()
                .find(|own| own.name.eq_ignore_ascii_case(fragment_name))?;
            adb.best(&found.name, entry)
        });
    let found: Vec<&Fragment> = attach.into_iter().chain(player).collect();
    if found.is_empty() {
        return None;
    }
    let hit = match (weapon, body) {
        (Some(weapon), Some(body)) => fragment_attack(
            sources,
            rows,
            weapon,
            body.as_ref(),
            entry,
            action_name,
            fragment_name,
        )
        .map_err(|why| {
            // A fragment without a hit clip is no fault; a hit that cannot be built is.
            if !why.ends_with(NO_HIT_CLIP) && !why.contains(NO_PROJECTILE_SPELL) {
                skipped.push((format!("{action_name} {entry:?}"), why));
            }
        })
        .ok(),
        _ => None,
    };
    let length_ms = hit.as_ref().map_or_else(
        || {
            player
                .and_then(|fragment| sources.bodies.fragment_length_s(fragment))
                .map_or(0, ms)
        },
        |hit| hit.length_ms,
    );
    Some(FragmentRow {
        name: fragment_name.to_owned(),
        tags: entry.iter().map(|tag| (*tag).to_owned()).collect(),
        scopes: sources.controller.scopes_of(fragment_name, entry).to_vec(),
        length_ms,
        loops: found.iter().any(|fragment| ends_in_loop(fragment)),
        markers: markers_of(&found),
        transitions: transitions_of(&found, action_list, &sources.actions),
        casts: clip_casts((sources, rows, data), &found, entry, hit.is_some(), skipped),
        hit,
    })
}

/// The `CAGE-CastSpell` clips of `fragments` (the first that holds any: the weapon's attach
/// entry, then the player's, as [`fragment_attack`] reads them) that play for `tags`, as clip
/// casts by start. A clip whose spell the fragment's hit fires is left out (with `has_hit`, a
/// spell with a damage row, ranged attack and prefab: [`BundleRows::fires_as_hit`]), and so is
/// a clip whose condition never holds for `tags`; a spell without a row goes into `skipped`.
fn clip_casts(
    (sources, rows, data): (&AnimationSources, &BundleRows, &AbilityRows<'_>),
    fragments: &[&Fragment],
    tags: &[&str],
    has_hit: bool,
    skipped: &mut Vec<(String, String)>,
) -> Vec<ClipCast> {
    let Some(fragment) = fragments
        .iter()
        .find(|fragment| fragment.clips_of(CAST_CLIP).next().is_some())
    else {
        return Vec::new();
    };
    let mut casts = Vec::new();
    for clip in fragment.clips_of(CAST_CLIP) {
        let condition = match sources.clip_play(clip, tags) {
            ClipPlay::Always => None,
            ClipPlay::When(condition) => Some(condition),
            ClipPlay::Never => continue,
        };
        let Some(name) = clip.param(SPELL_NAME).filter(|name| !name.is_empty()) else {
            continue;
        };
        if has_hit && rows.fires_as_hit(name) {
            continue;
        }
        let Some(spell) = data.spell(name, sources, skipped, true) else {
            skipped.push((name.to_owned(), "cast clip spell: no row".to_owned()));
            continue;
        };
        casts.push(ClipCast {
            start_ms: ms(clip.start_s),
            condition,
            spell,
        });
    }
    casts.sort_by_key(|cast| cast.start_ms);
    casts
}

/// The ability list of the grid list `list`, whose action list is `action_list`.
fn list_of(
    (sources, rows, data): (&AnimationSources, &BundleRows, &AbilityRows<'_>),
    list: &GridList,
    action_list: &ActionList,
    possible: &[String],
    skipped: &mut Vec<(String, String)>,
) -> AbilityList {
    let actions = &action_list.actions;
    let label = list.weapon_classes.join("+");
    let cell = stance_of(rows, &list.weapon_classes);
    if cell.is_none() {
        skipped.push((label, "no weapon stance has these item classes".to_owned()));
    }
    let weapon = cell.and_then(|cell| rows.weapons.get(cell));
    let body = weapon.map(|weapon| weapon_body(&sources.bodies, weapon));
    let mut fragments: Vec<FragmentRow> = Vec::new();
    // Each fragment an action plays, then each one a transition switches a running action to,
    // with the action it belongs to.
    let mut wanted: Vec<(String, String)> = actions
        .iter()
        .filter(|action| !action.fragment.is_empty())
        .map(|action| (action.name.clone(), action.fragment.clone()))
        .collect();
    let mut next = 0;
    while let Some((action_name, fragment_name)) = wanted.get(next).cloned() {
        next += 1;
        if fragments
            .iter()
            .any(|fragment| fragment.name.eq_ignore_ascii_case(&fragment_name))
        {
            continue;
        }
        for entry_tags in entry_tags_of(sources, &fragment_name, possible) {
            let entry: Vec<&str> = entry_tags.iter().map(String::as_str).collect();
            let row = fragment_row(
                (sources, rows, data, action_list),
                (weapon, body.as_ref()),
                &action_name,
                &fragment_name,
                &entry,
                skipped,
            );
            let Some(row) = row else {
                continue;
            };
            wanted.extend(
                row.transitions
                    .iter()
                    .filter_map(|transition| match &transition.to {
                        TransitionTo::Fragment(fragment) => {
                            Some((action_name.clone(), fragment.clone()))
                        }
                        TransitionTo::Action(_) => None,
                    }),
            );
            fragments.push(row);
        }
    }
    let mut cooldown_ids = Vec::new();
    let mut cost_ids = Vec::new();
    let list_actions: Vec<ListAction> = actions
        .iter()
        .map(|action| {
            for condition in action.activation.iter().chain(&action.deactivation) {
                tested_ids(condition, &mut cooldown_ids, &mut cost_ids);
            }
            for cast in &action.casts {
                tested_ids(&cast.condition, &mut cooldown_ids, &mut cost_ids);
            }
            if let Some(ability) = &action.ability {
                cooldown_ids.extend(ability.starts_cooldowns.iter().cloned());
                cooldown_ids.extend(ability.needs_ready.iter().cloned());
                cost_ids.extend(ability.mana_cost.iter().cloned());
            }
            ListAction {
                name: action.name.clone(),
                fragment: action.fragment.clone(),
                activation: action.activation.clone(),
                deactivation: action.deactivation.clone(),
                tag_activities: action.tag_activities.clone(),
                ability: action.ability.clone(),
                charge_take: action.charge_take.clone(),
                move_clears: action.move_clears.clone(),
                group_clears: action.group_clears.clone(),
                casts: action
                    .casts
                    .iter()
                    .filter_map(|cast| {
                        let spell = data.spell(&cast.spell, sources, skipped, true);
                        if spell.is_none() {
                            skipped.push((
                                action.name.clone(),
                                format!("spell {}: no row", cast.spell),
                            ));
                        }
                        Some(AbilityCast {
                            condition: cast.condition.clone(),
                            kind: cast.kind,
                            spell: spell?,
                        })
                    })
                    .collect(),
            }
        })
        .collect();
    let cooldowns_ms: BTreeMap<String, u64> = cooldown_ids
        .iter()
        .filter_map(|id| data.cooldowns.get(&id.to_lowercase()).cloned())
        .collect();
    for id in &cooldown_ids {
        if !cooldowns_ms.keys().any(|own| own.eq_ignore_ascii_case(id)) {
            skipped.push((id.clone(), "no cooldown row".to_owned()));
        }
    }
    let mana_costs: BTreeMap<String, f32> = cost_ids
        .iter()
        .filter_map(|id| data.mana.get(&id.to_lowercase()).cloned())
        .collect();
    let tag_groups = groups_of(&sources.tags, &list_actions);
    AbilityList {
        weapon_classes: list.weapon_classes.clone(),
        actions: list_actions,
        fragments,
        cooldowns_ms,
        mana_costs,
        tag_groups,
    }
}

/// The groups of the tag definition `tags` that hold a tag the tag activities of `actions` name
/// or that their `ClearMannequinTagGroup` activities clear, in file order.
fn groups_of(tags: &TagDefinition, actions: &[ListAction]) -> Vec<TagGroup> {
    let named: Vec<&str> = actions
        .iter()
        .flat_map(|action| &action.tag_activities)
        .flat_map(|activity| {
            activity
                .default
                .iter()
                .chain(activity.cases.iter().map(|(_, case)| case))
        })
        .map(|case| case.tag.as_str())
        .collect();
    let cleared: Vec<&str> = actions
        .iter()
        .flat_map(|action| &action.group_clears)
        .map(|clear| clear.group.as_str())
        .collect();
    tags.groups()
        .iter()
        .filter(|group| {
            cleared
                .iter()
                .any(|name| name.eq_ignore_ascii_case(&group.name))
                || group
                    .tags
                    .iter()
                    .any(|tag| named.iter().any(|own| own.eq_ignore_ascii_case(tag)))
        })
        .cloned()
        .collect()
}

/// The ability table of `sources` and the data `tables`, with what it left out.
pub fn build_abilities(
    sources: &AnimationSources,
    rows: &BundleRows,
    tables: &Tables,
) -> (PlayerAbilities, PlayerAbilitiesReport) {
    let data = AbilityRows::of(tables);
    let mut report = PlayerAbilitiesReport::default();
    let lists: Vec<AbilityList> = sources
        .grid
        .iter()
        .filter_map(rune_or_weapon_list)
        .filter_map(|list| {
            let list = &list;
            let path = list.pak_path();
            let Some(index) = sources.action_paths.iter().position(|own| *own == path) else {
                report
                    .skipped
                    .push((path, "the action list is not in the paks".to_owned()));
                return None;
            };
            Some(list_of(
                (sources, rows, &data),
                list,
                &sources.actions[index],
                &possible_tags(sources, rows, list),
                &mut report.skipped,
            ))
        })
        .collect();
    report.lists = lists.len();
    report.actions = lists.iter().map(|list| list.actions.len()).sum();
    let inputs = input_names(sources, &mut report.skipped);
    report.inputs = inputs.len();
    report.skipped.sort();
    report.skipped.dedup();
    (PlayerAbilities { lists, inputs }, report)
}

/// The grid's ability list `list` as the engine runs it: a list with `WeaponRequirements` as it
/// is, the heart rune list ([`RUNE_LIST_FILE`]) on the heart rune item class, any other list
/// (the character's own actions) not at all.
fn rune_or_weapon_list(list: &GridList) -> Option<GridList> {
    if !list.weapon_classes.is_empty() {
        return Some(list.clone());
    }
    list.pak_path().ends_with(RUNE_LIST_FILE).then(|| GridList {
        weapon_classes: vec![HEARTGEM_CLASS.to_owned()],
        ..list.clone()
    })
}

/// The client's input action names in input-number order, from the input profile of
/// `sources` ([`nw_formats::input_profile`]); none, with the reason in `skipped`, when it is
/// missing or does not read.
fn input_names(sources: &AnimationSources, skipped: &mut Vec<(String, String)>) -> Vec<String> {
    let Some(profile) = sources.input_files.get(INPUT_PROFILE) else {
        skipped.push((INPUT_PROFILE.to_owned(), "not in the paks".to_owned()));
        return Vec::new();
    };
    input_actions(profile, &|path| sources.input_files.get(path).cloned()).unwrap_or_else(|why| {
        skipped.push((INPUT_PROFILE.to_owned(), why.to_string()));
        Vec::new()
    })
}

#[cfg(test)]
mod tests {
    use nw_content::player_attacks::Flight;

    use super::*;

    const PROFILE: &str = "FireBall";
    const SIEGE: &str = "Siege";
    const BEAM: &str = "Beam";
    const PREFAB: &str = "Items/Weapons/FireSiege_Projectile_Scorched_Earth";
    const RANGE_M: f32 = 30.0;
    const RADIUS_M: f32 = 0.3;
    const FLIGHT: Flight = Flight {
        base_speed_mps: 25.0,
        extra_speed_mps: 0.0,
        time_for_max_speed_s: 0.0,
        gravity_mps2: 0.0,
        lifetime_s: 2.0,
    };

    fn sources() -> AnimationSources {
        AnimationSources {
            player: Vec::new(),
            attach: HashMap::new(),
            actions: Vec::new(),
            action_paths: Vec::new(),
            grid: Vec::new(),
            controller: nw_formats::mannequin::ControllerDef::default(),
            tags: nw_formats::mannequin::TagDefinition::default(),
            sheathe: None,
            reactions: Vec::new(),
            ranged: HashMap::from([
                (
                    (PROFILE.to_owned(), SIEGE.to_owned()),
                    (RANGE_M, RADIUS_M, false),
                ),
                ((PROFILE.to_owned(), BEAM.to_owned()), (RANGE_M, 0.0, true)),
            ]),
            flights: HashMap::from([(PREFAB.to_lowercase(), FLIGHT)]),
            input_files: HashMap::new(),
            bodies: crate::melee_shapes::test_support::bodies(),
        }
    }

    fn row(name: &str, prefab: &str) -> SpellData {
        serde_json::from_value(serde_json::json!({
            "spell_id": "Spell_Ability_Firestaff_Fireball",
            "ranged_attack_profile": PROFILE,
            "ranged_attack_name": name,
            "spell_prefab_path": prefab,
        }))
        .expect("row")
    }

    #[test]
    fn a_transition_leads_to_the_action_of_its_fragment_or_switches_the_fragment() {
        use nw_formats::mannequin::AnimDatabase;

        /// The life staff's ready fragment, cut (`player_magicstaff_heal.adb`, build 25810808):
        /// it goes on with the aim loop, which no action plays, and a cast action plays `Cast`.
        const ADB: &str = r#"<AnimDB><FragmentList>
 <Ready><Fragment Tags="MagicStaff"><ProcLayer>
  <Blend ExitTime="0.4"/><Procedural type="CAGE-TransitionInstant"><ProceduralParams><Input value="Test_AlwaysTrue"/><NewFragment value="Aim"/><NewAction value=""/></ProceduralParams></Procedural>
  <Blend ExitTime="0"/><Procedural type="CAGE-TransitionInstant"><ProceduralParams><Input value="attack_shoot"/><NewFragment value="Cast"/><NewAction value=""/></ProceduralParams></Procedural>
 </ProcLayer></Fragment></Ready>
</FragmentList></AnimDB>"#;
        const ACTIONS: &str = r#"<ActionList><Actions>
 <Action Name="ReadyAction" FragmentName="Ready"/>
 <Action Name="CastAction" FragmentName="Cast"/>
</Actions></ActionList>"#;
        let adb = AnimDatabase::parse(ADB).expect("adb");
        let list = ActionList::parse(ACTIONS).expect("actions");
        let ready = adb.best("Ready", &["MagicStaff"]).expect("fragment");
        let transitions = transitions_of(&[ready], &list, &[]);
        let leads: Vec<(&TransitionTo, Option<&str>)> = transitions
            .iter()
            .map(|transition| (&transition.to, transition.input.as_deref()))
            .collect();
        assert_eq!(
            leads,
            [
                (&TransitionTo::Fragment("Aim".to_owned()), None),
                (
                    &TransitionTo::Action("CastAction".to_owned()),
                    Some("attack_shoot")
                ),
            ]
        );
    }

    #[test]
    fn a_buffered_clip_keeps_a_press_for_the_instant_clip_after_it() {
        use nw_formats::mannequin::AnimDatabase;

        /// The flail's Slam fragment, cut (`player_flail.adb`, build 25810808): one layer
        /// buffers the Blast from 0.1 s and takes it from 1.4 s; another layer has an instant
        /// clip with no buffer.
        const ADB: &str = r#"<AnimDB><FragmentList>
 <Slam><Fragment Tags="Flail"><ProcLayer>
  <Blend ExitTime="0.1"/><Procedural type="CAGE-TransitionBuffered"><ProceduralParams><Condition value="CanAttack_Flail_Blast"/><NewFragment value=""/><NewAction value="Ability_Flail_Blast"/></ProceduralParams></Procedural>
  <Blend ExitTime="1.3"/><Procedural type="CAGE-TransitionInstant"><ProceduralParams><Condition value="CanAttack_Flail_Blast"/><NewFragment value=""/><NewAction value="Ability_Flail_Blast"/></ProceduralParams></Procedural>
 </ProcLayer><ProcLayer>
  <Blend ExitTime="1.4"/><Procedural type="CAGE-TransitionInstant"><ProceduralParams><Input value="attack_primary_virtual"/><NewFragment value=""/><NewAction value="Attack"/></ProceduralParams></Procedural>
 </ProcLayer></Fragment></Slam>
</FragmentList></AnimDB>"#;
        const ACTIONS: &str = r#"<ActionList><Actions>
 <Action Name="Ability_Flail_Blast" FragmentName="Blast"/>
</Actions>
<Conditions><And name="CanAttack_Flail_Blast"><IfMannequinTag TagName="Flail"/></And></Conditions>
</ActionList>"#;
        let adb = AnimDatabase::parse(ADB).expect("adb");
        let list = ActionList::parse(ACTIONS).expect("actions");
        let slam = adb.best("Slam", &["Flail"]).expect("fragment");
        let transitions = transitions_of(&[slam], &list, &[]);
        let windows: Vec<(&TransitionTo, Option<u64>, u64)> = transitions
            .iter()
            .map(|transition| {
                (
                    &transition.to,
                    transition.buffer_start_ms,
                    transition.start_ms,
                )
            })
            .collect();
        assert_eq!(
            windows,
            [
                (
                    &TransitionTo::Action("Ability_Flail_Blast".to_owned()),
                    Some(100),
                    1_400
                ),
                (&TransitionTo::Action("Attack".to_owned()), None, 1_400),
            ]
        );
        assert_eq!(
            transitions[0].condition,
            list.resolved_condition("CanAttack_Flail_Blast"),
            "the lower-case name resolves"
        );
    }

    /// The fire staff's Burn Out loop, cut (`player_magicstaff_fire.adb`, build 25810808): its
    /// clip loops from 0 s, `BlockDisabled` is the last clip of its layer, and the transition
    /// to `Ability_Fire_Staff_Speed_Stop` from 0.867 s too; a marker with a clip after it ends
    /// there.
    #[test]
    fn a_looping_fragment_keeps_its_open_clips_without_an_end() {
        use nw_formats::mannequin::AnimDatabase;

        const ADB: &str = r#"<AnimDB><FragmentList>
 <Speed_Loop><Fragment Tags="MagicStaff+Fire">
  <AnimLayer><Blend ExitTime="0" StartTime="0" Duration="0.00077056885"/><Animation name="elm_fire_stf_dash_loop" flags="Loop"/></AnimLayer>
  <ProcLayer><Blend ExitTime="0"/><Procedural type="CAGE-Named"><ProceduralParams><Name value="BlockDisabled"/></ProceduralParams></Procedural></ProcLayer>
  <ProcLayer><Blend ExitTime="0"/><Procedural type="CAGE-Named"><ProceduralParams><Name value="Ability_Startup"/></ProceduralParams></Procedural><Blend ExitTime="0.3"/><Procedural type=""/></ProcLayer>
  <ProcLayer><Blend ExitTime="0.86666667"/><Procedural type="CAGE-TransitionInstant"><ProceduralParams><Input value=""/><Condition value=""/><NewFragment value=""/><NewAction value="Speed_Stop"/></ProceduralParams></Procedural></ProcLayer>
 </Fragment></Speed_Loop>
 <Speed_Stop><Fragment Tags="MagicStaff+Fire">
  <AnimLayer><Blend ExitTime="0"/><Animation name="elm_fire_stf_dash_end"/><Blend ExitTime="0.5"/><Animation name=""/></AnimLayer>
 </Fragment></Speed_Stop>
</FragmentList></AnimDB>"#;
        const ACTIONS: &str = r#"<ActionList><Actions>
 <Action Name="Speed_Loop" FragmentName="Speed_Loop"/>
 <Action Name="Speed_Stop" FragmentName="Speed_Stop"/>
</Actions></ActionList>"#;
        const STARTUP_END_MS: u64 = 300;
        const STOP_START_MS: u64 = 867;
        let adb = AnimDatabase::parse(ADB).expect("adb");
        let list = ActionList::parse(ACTIONS).expect("actions");
        let tags = ["MagicStaff", "Fire"];
        let looped = adb.best("Speed_Loop", &tags).expect("loop");
        assert!(ends_in_loop(looped));
        assert!(
            !ends_in_loop(adb.best("Speed_Stop", &tags).expect("stop")),
            "an empty clip ends the layer"
        );
        let markers = markers_of(&[looped]);
        let ends: Vec<(&str, Option<u64>)> = markers
            .iter()
            .map(|marker| (marker.name.as_str(), marker.end_ms))
            .collect();
        assert_eq!(
            ends,
            [
                ("BlockDisabled", None),
                ("Ability_Startup", Some(STARTUP_END_MS))
            ]
        );
        let transitions = transitions_of(&[looped], &list, &[]);
        assert_eq!(transitions.len(), 1);
        assert_eq!(
            transitions[0].to,
            TransitionTo::Action("Speed_Stop".to_owned())
        );
        assert_eq!(
            (transitions[0].start_ms, transitions[0].end_ms),
            (STOP_START_MS, None)
        );
    }

    /// The musket's Shooter's Stance ready action, cut (`playeractions_ability_musket.actionlist`,
    /// build 25810808): it sets `Crouch` and `HeavyAim` (one in a branch), unsets `Aim` and
    /// sets `Stand` as it stops; another action of the list sets `Prone`.
    #[test]
    fn an_action_list_sets_the_tags_of_its_set_cases() {
        const ACTIONS: &str = r#"<ActionList><Actions>
 <Action Name="Musket_ShootersStance_Ready" FragmentName="Ability_Musket_ShootersStance_Ready">
  <Activities>
   <SetMannequinTag><Default TagName="HeavyAim" OnEnter="Set" OnExit="Unset"/></SetMannequinTag>
   <IfThenElse><IfCondition><IfMannequinTag TagName="Stand"/></IfCondition><ThenActivity><Group>
    <SetMannequinTag><Default TagName="Crouch" OnEnter="Set" OnExit="NoEffect"/></SetMannequinTag>
   </Group></ThenActivity></IfThenElse>
   <SetMannequinTag><Default TagName="Aim" OnEnter="Unset" OnExit="NoEffect"/></SetMannequinTag>
   <SetMannequinTag><Default TagName="Stand" OnEnter="NoEffect" OnExit="Set"/></SetMannequinTag>
  </Activities>
 </Action>
 <Action Name="Other" FragmentName="Other">
  <Activities><SetMannequinTag><Default TagName="Prone" OnEnter="Set"/></SetMannequinTag></Activities>
 </Action>
</Actions></ActionList>"#;
        let list = ActionList::parse(ACTIONS).expect("actions");
        assert_eq!(tags_set_in(&list), ["Crouch", "HeavyAim", "Prone", "Stand"]);
    }

    /// The bow's Penetrating Shot aim, cut (`playeractions_ability_bow.actionlist` and
    /// `playermaletags.xml`, build 25810808): it sets `PenetratingAim` and clears the `Aiming`
    /// group as it stops, and sets `AimDownSights`, in no group. The list keeps the `Aiming`
    /// group and the `Magic` group that one of its actions names a tag of, not the `Posture`
    /// group that none names.
    #[test]
    fn a_list_keeps_the_tag_groups_its_actions_set_or_clear() {
        const ACTIONS: &str = r#"<ActionList><Actions>
 <Action Name="Bow_Penetrating_Aim_SubState" FragmentName="Bow_Aim_UpperBody"><Activities>
  <SetMannequinTag><Default TagName="PenetratingAim" OnEnter="Set" OnExit="NoEffect"/>
  </SetMannequinTag>
  <SetMannequinTag><Default TagName="AimDownSights" OnEnter="Set" OnExit="Unset"/>
  </SetMannequinTag>
  <ClearMannequinTagGroup><Default TagGroupName="Aiming" OnEnter="NoEffect" OnExit="Clear"/>
  </ClearMannequinTagGroup>
 </Activities></Action>
 <Action Name="Other" FragmentName="Other"><Activities>
  <SetMannequinTag><Default TagName="Fire" OnEnter="Set" OnExit="Unset"/></SetMannequinTag>
 </Activities></Action>
</Actions></ActionList>"#;
        const TAGS: &str = r#"<TagDefinition version="2"><Tags>
 <Group name="Posture"><Tag name="Stand"/><Tag name="Crouch"/></Group>
 <Group name="Aiming"><Tag name="Aim"/><Tag name="HeavyAim"/><Tag name="PenetratingAim"/></Group>
 <Group name="Magic"><Tag name="Heal"/><Tag name="Fire"/></Group>
 <Tag name="AimDownSights"/>
</Tags></TagDefinition>"#;
        let list = ActionList::parse(ACTIONS).expect("actions");
        let actions: Vec<ListAction> = list
            .actions
            .iter()
            .map(|action| ListAction {
                name: action.name.clone(),
                fragment: action.fragment.clone(),
                activation: None,
                deactivation: None,
                tag_activities: action.tag_activities.clone(),
                ability: None,
                casts: Vec::new(),
                charge_take: None,
                move_clears: Vec::new(),
                group_clears: action.group_clears.clone(),
            })
            .collect();
        let tags = TagDefinition::parse(TAGS).expect("tags");
        let groups: Vec<String> = groups_of(&tags, &actions)
            .into_iter()
            .map(|group| group.name)
            .collect();
        assert_eq!(groups, ["Aiming", "Magic"]);
    }

    /// The bow's aim fragment, cut (`player_bow.adb`, build 25810808): a `Bow` entry, a
    /// `Bow+PenetratingAim` one, a crouched one and an oil one. A bow holder whose lists set
    /// `PenetratingAim` but never `Crouch` can play the first two; an entry with fragment tags is
    /// no option of a tag state.
    #[test]
    fn a_fragment_keeps_the_entries_its_weapon_can_play() {
        use nw_formats::mannequin::AnimDatabase;

        const ADB: &str = r#"<AnimDB><FragmentList>
 <Bow_Aim_UpperBody>
  <Fragment Tags="Bow+Crouch+PenetratingAim"/>
  <Fragment Tags="Bow+PenetratingAim"/>
  <Fragment Tags="Bow"/>
  <Fragment Tags="Oil+Bow" FragTags="FireOil"/>
 </Bow_Aim_UpperBody>
</FragmentList></AnimDB>"#;
        let mut sources = sources();
        sources.player = vec![AnimDatabase::parse(ADB).expect("adb")];
        let possible: Vec<String> = ["Bow", "LongBow", "PenetratingAim", "Oil"]
            .map(str::to_owned)
            .to_vec();
        assert_eq!(
            entry_tags_of(&sources, "bow_aim_upperbody", &possible),
            [vec!["Bow", "PenetratingAim"], vec!["Bow"]]
        );
    }

    /// A bow list can hold the tags of both bow stances (`Bow` for the tutorial and mob bows,
    /// `Bow,LongBow` for the player bows `BowT1` to `BowT5`), those its own and the archery
    /// list's actions set, and no tag of another weapon's stance or list.
    #[test]
    fn a_list_can_hold_its_stances_and_its_weapons_list_tags() {
        const ARCHERY: &str = "archery.actionlist";
        const ABILITY: &str = "ability_bow.actionlist";
        const SWORD: &str = "sword.actionlist";
        let classes = |list: &[&str]| -> BTreeSet<String> {
            list.iter().map(|class| (*class).to_owned()).collect()
        };
        let rows = BundleRows::with_weapon_classes(BTreeMap::from([
            ("Bow".to_owned(), classes(&["Bow"])),
            ("Bow,LongBow".to_owned(), classes(&["Bow"])),
            ("1H_Melee,Sword".to_owned(), classes(&["Sword"])),
        ]));
        let setting = |tag: &str| {
            ActionList::parse(&format!(
                r#"<ActionList><Actions><Action Name="A" FragmentName="A"><Activities>
<SetMannequinTag><Default TagName="{tag}" OnEnter="Set" OnExit="Unset"/></SetMannequinTag>
</Activities></Action></Actions></ActionList>"#
            ))
            .expect("actions")
        };
        let grid = |path: &str, class: &str| GridList {
            path: path.to_owned(),
            aliased: Vec::new(),
            weapon_classes: vec![class.to_owned()],
        };
        let mut sources = sources();
        sources.grid = vec![
            grid(ARCHERY, "Bow"),
            grid(ABILITY, "Bow"),
            grid(SWORD, "Sword"),
        ];
        sources.actions = vec![setting("Aim"), setting("PenetratingAim"), setting("Block")];
        sources.action_paths = [ARCHERY, ABILITY, SWORD].map(str::to_owned).to_vec();
        assert_eq!(
            possible_tags(&sources, &rows, &sources.grid[1]),
            ["Aim", "Bow", "LongBow", "PenetratingAim"]
        );
    }

    #[test]
    fn a_ranged_spell_flies_as_its_prefab_and_a_hit_scan_does_not() {
        let sources = sources();
        assert_eq!(
            spell_projectile(&sources, PROFILE, SIEGE, &row(SIEGE, PREFAB)),
            Some(SpellProjectile {
                range_m: RANGE_M,
                radius_m: RADIUS_M,
                flight: Some(FLIGHT),
            }),
        );
        let beam = spell_projectile(&sources, PROFILE, BEAM, &row(BEAM, "Items/None"));
        assert_eq!(beam.map(|beam| beam.flight), Some(None), "a hit scan");
        assert_eq!(
            spell_projectile(&sources, PROFILE, SIEGE, &row(SIEGE, "Items/None")),
            None,
            "no flight"
        );
        assert_eq!(
            spell_projectile(&sources, PROFILE, "Unknown", &row("Unknown", PREFAB)),
            None,
            "no ranged attack"
        );
    }

    #[test]
    fn a_spell_keeps_its_clear_rules_and_its_secondary_one_level_deep() {
        const WELL: &str = "Spell_GreatAxe_GravityWell_Projectile";
        const VORTEX: &str = "Spell_GreatAxe_GravityWell_Vortex";
        const LOST: &str = "Spell_Lost";
        let well: SpellData = serde_json::from_value(serde_json::json!({
            "spell_id": WELL,
            "secondary_spell_id": VORTEX,
        }))
        .expect("row");
        let vortex: SpellData = serde_json::from_value(serde_json::json!({
            "spell_id": VORTEX,
            "clear_on_exit": "1",
            "clear_on_end": true,
            "secondary_spell_id": WELL,
        }))
        .expect("row");
        let lost: SpellData = serde_json::from_value(serde_json::json!({
            "spell_id": LOST,
            "secondary_spell_id": "Spell_Nowhere",
        }))
        .expect("row");
        let data = AbilityRows {
            cooldowns: HashMap::new(),
            mana: HashMap::new(),
            spells: HashMap::from([
                (WELL.to_lowercase(), &well),
                (VORTEX.to_lowercase(), &vortex),
                (LOST.to_lowercase(), &lost),
            ]),
        };
        let mut skipped = Vec::new();
        let spell = data
            .spell(WELL, &sources(), &mut skipped, true)
            .expect("spell");
        let secondary = spell.secondary.expect("secondary");
        assert_eq!(secondary.id, VORTEX);
        assert!(secondary.clear_on_exit && secondary.clear_on_end);
        assert!(secondary.secondary.is_none(), "one level");
        assert!(!spell.clear_on_exit && !spell.clear_on_end);
        assert!(skipped.is_empty());
        let lost = data
            .spell(LOST, &sources(), &mut skipped, true)
            .expect("spell");
        assert!(lost.secondary.is_none());
        assert_eq!(skipped.len(), 1, "{skipped:?}");
    }

    #[test]
    fn a_stance_whose_tags_name_the_class_wins_over_a_tool_of_that_class() {
        let classes = |list: &[&str]| -> BTreeSet<String> {
            list.iter().map(|class| (*class).to_owned()).collect()
        };
        let rows = BundleRows::with_weapon_classes(BTreeMap::from([
            ("1H_FleshingKnife".to_owned(), classes(&["Sword", "Weapon"])),
            ("1H_Melee,Sword".to_owned(), classes(&["Sword", "Weapon"])),
            (
                "2H_Melee,GreatAxe".to_owned(),
                classes(&["2HAxe", "Weapon"]),
            ),
        ]));
        let of = |class: &str| stance_of(&rows, &[class.to_owned()]).cloned();
        assert_eq!(of("Sword").as_deref(), Some("1H_Melee,Sword"));
        assert_eq!(
            of("2HAxe").as_deref(),
            Some("2H_Melee,GreatAxe"),
            "by item class"
        );
        assert_eq!(of("Dagger"), None);
    }
}
