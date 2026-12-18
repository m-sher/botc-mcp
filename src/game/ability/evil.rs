//! Poisoner, Imp kill, starpass, Mayor bounce (§9.4–9.5, §11.3–11.4).

use crate::comms::PrivateMessage;
use crate::game::ids::SeatId;
use crate::game::phase::NightStep;
use crate::game::st_policy::{MayorRedirectChoice, PendingHostDecision};
use crate::game::state::Game;
use crate::game::win;
use crate::roles::{Character, CharacterType, Team};

use super::protect::{is_demon_killable, is_monk_protected, is_soldier_immune};

/// Outcome of [`try_demon_kill`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KillResult {
    /// Target already dead — kill sinks with no public death.
    Sank,
    /// No death (Monk, Soldier, Mayor nobody, or Imp poisoned).
    Survived,
    /// A seat died to the demon (normal kill or Mayor bounce victim).
    Died(SeatId),
    /// Imp self-kill; a living Minion became the Imp.
    Starpass { dead_imp: SeatId, new_imp: SeatId },
    /// Night paused for host Mayor bounce or starpass pick (`game.pending_host`).
    NeedsHost,
}

/// Clear `poisoned` on every seat (start of Poisoner step).
pub fn clear_poisons(game: &mut Game) {
    for seat in &mut game.seats {
        seat.poisoned = false;
    }
}

/// Poison ends when the Poisoner dies or stops being the Poisoner (starpass, etc.).
///
/// Spec: active poison ends immediately when the Poisoner leaves play.
pub fn on_poisoner_left_play(game: &mut Game) {
    clear_poisons(game);
}

/// Mark `target` poisoned (Poisoner ability not disabled).
pub fn apply_poison(game: &mut Game, target: SeatId) {
    if let Some(t) = game.seats.iter_mut().find(|s| s.id == target) {
        t.poisoned = true;
    }
}

/// Resolve Imp night kill / starpass (spec §9.5).
///
/// `demon_seat` is the acting Imp. Side-effects: deaths, Ravenkeeper queue insert,
/// private `YouAre` on starpass, optional win check.
pub fn try_demon_kill(game: &mut Game, demon_seat: SeatId, target: SeatId) -> KillResult {
    let imp_disabled = game
        .seats
        .iter()
        .find(|s| s.id == demon_seat)
        .map(|s| !s.alive || s.ability_disabled())
        .unwrap_or(true);
    if imp_disabled {
        return KillResult::Survived;
    }

    if target == demon_seat {
        if is_monk_protected(game, target) {
            return KillResult::Survived;
        }
        return resolve_starpass(game, demon_seat);
    }

    kill_chain(game, target)
}

fn resolve_starpass(game: &mut Game, imp_seat: SeatId) -> KillResult {
    // Do not mark the Imp dead until the host resolves starpass. During the pause,
    // public `alive` must still be true so polling does not leak that a starpass is underway.
    let mut living_minions: Vec<SeatId> = game
        .seats
        .iter()
        .filter(|s| {
            s.alive
                && s.id != imp_seat
                && s.true_character
                    .is_some_and(|c| c.character_type() == CharacterType::Minion)
        })
        .map(|s| s.id)
        .collect();

    if living_minions.is_empty() {
        // §11.4: no minion → Imp dies and Good wins.
        mark_dead(game, imp_seat);
        win::win_check(game);
        return KillResult::Died(imp_seat);
    }

    // The Scarlet Woman's ability takes priority over ST discretion, including on starpass.
    if let Some(scarlet_woman) = win::eligible_scarlet_woman(game, win::living_count(game)) {
        living_minions.retain(|id| *id == scarlet_woman);
    }
    living_minions.sort_by_key(|id| id.0);
    game.pending_host = Some(PendingHostDecision::StarpassPick {
        minions: living_minions,
        dead_imp: imp_seat,
    });
    KillResult::NeedsHost
}

/// Finish starpass after host (or default) picks `new_imp` minion seat.
///
/// Marks the old Imp dead first, then converts the chosen minion.
pub(crate) fn complete_starpass(game: &mut Game, dead_imp: SeatId, new_imp: SeatId) -> KillResult {
    mark_dead(game, dead_imp);

    let was_poisoner = game
        .seats
        .iter()
        .find(|s| s.id == new_imp)
        .is_some_and(|s| s.true_character == Some(Character::Poisoner));

    if let Some(seat) = game.seats.iter_mut().find(|s| s.id == new_imp) {
        seat.true_character = Some(Character::Imp);
        seat.believed_character = None;
        seat.is_drunk_outsider = false;
    }
    // Poisoner who becomes Imp stops being Poisoner — active poison ends.
    if was_poisoner {
        on_poisoner_left_play(game);
    }
    game.private_inboxes.push(
        new_imp,
        PrivateMessage::YouAre {
            character_label: Character::Imp.display_name().to_string(),
            team: Team::Evil,
            rules_path: Character::Imp.rules_doc_path().to_string(),
            note: Some("You are now the Imp.".to_string()),
        },
    );

    win::win_check(game);
    KillResult::Starpass { dead_imp, new_imp }
}

/// Apply death chain for a non-self demon target (steps 1–6 of §9.5).
fn kill_chain(game: &mut Game, target: SeatId) -> KillResult {
    let Some(seat) = game.seats.iter().find(|s| s.id == target) else {
        return KillResult::Sank;
    };
    if !seat.alive {
        return KillResult::Sank;
    }

    if is_monk_protected(game, target) {
        return KillResult::Survived;
    }
    if is_soldier_immune(game, target) {
        return KillResult::Survived;
    }

    // Mayor bounce (§11.3) — host chooses; do not auto-resolve.
    let is_mayor = seat.true_character == Some(Character::Mayor) && !seat.ability_disabled();
    if is_mayor {
        return mayor_request_host(game, target);
    }

    die_from_demon(game, target);
    KillResult::Died(target)
}

fn mayor_request_host(game: &mut Game, mayor: SeatId) -> KillResult {
    let mut living_others: Vec<SeatId> = game
        .seats
        .iter()
        .filter(|s| s.alive && s.id != mayor)
        .map(|s| s.id)
        .collect();
    living_others.sort_by_key(|id| id.0);
    game.pending_host = Some(PendingHostDecision::MayorRedirect {
        mayor,
        living_others,
    });
    KillResult::NeedsHost
}

/// Apply host Mayor redirect choice (or skip default).
pub(crate) fn resolve_mayor_host_choice(
    game: &mut Game,
    mayor: SeatId,
    choice: MayorRedirectChoice,
) -> KillResult {
    match choice {
        MayorRedirectChoice::KillMayor => {
            die_from_demon(game, mayor);
            KillResult::Died(mayor)
        }
        MayorRedirectChoice::Nobody => KillResult::Survived,
        MayorRedirectChoice::KillOther { target } => {
            if target == mayor {
                die_from_demon(game, mayor);
                return KillResult::Died(mayor);
            }
            // Non-killable / dead / missing → nobody dies (Survived).
            if !is_demon_killable(game, target) {
                return KillResult::Survived;
            }
            // Avoid bouncing onto Imp or chaining active Mayors.
            let Some(s) = game.seats.iter().find(|x| x.id == target) else {
                return KillResult::Survived;
            };
            if s.true_character == Some(Character::Imp) {
                return KillResult::Survived;
            }
            if s.true_character == Some(Character::Mayor) && !s.ability_disabled() {
                return KillResult::Survived;
            }
            die_from_demon(game, target);
            KillResult::Died(target)
        }
    }
}

/// Mark dead, track night death, maybe insert Ravenkeeper wake / SW conversion.
fn die_from_demon(game: &mut Game, seat: SeatId) {
    // Snapshot before death mutations. RK wake follows *player-facing* character so a
    // Drunk-face-Ravenkeeper still wakes; disabled real RK also wakes (false info).
    let (faces_as_rk, is_poisoner, is_imp) = game
        .seats
        .iter()
        .find(|s| s.id == seat)
        .map(|s| {
            let face = s.visible_character();
            (
                face == Some(Character::Ravenkeeper),
                s.true_character == Some(Character::Poisoner),
                s.true_character == Some(Character::Imp),
            )
        })
        .unwrap_or((false, false, false));

    let alive_before = win::living_count(game);
    mark_dead(game, seat);

    if is_poisoner {
        on_poisoner_left_play(game);
    }

    // Ravenkeeper death-wake: face role (true or Drunk face), even when ability_disabled.
    if faces_as_rk {
        insert_ravenkeeper_wake(game, seat);
    }

    // Non-starpass Imp death: Scarlet Woman may convert (alive_before includes Imp).
    if is_imp {
        win::apply_demon_death(game, seat, alive_before);
    }

    win::win_check(game);
}

fn mark_dead(game: &mut Game, seat: SeatId) {
    if let Some(s) = game.seats.iter_mut().find(|x| x.id == seat) {
        if !s.alive {
            return;
        }
        s.alive = false;
        // Ghost vote available remains true until a yes vote is cast (day).
    }
    if !game.deaths_tonight.contains(&seat) {
        game.deaths_tonight.push(seat);
    }
}

/// Insert Ravenkeeper step immediately after the current night cursor step.
fn insert_ravenkeeper_wake(game: &mut Game, seat: SeatId) {
    // Avoid duplicate if queue already has this RK wake.
    let already = game
        .night_queue
        .iter()
        .any(|s| matches!(s, NightStep::Ravenkeeper { seat: rk } if *rk == seat));
    if already {
        return;
    }
    let insert_at = (game.night_cursor + 1).min(game.night_queue.len());
    game.night_queue
        .insert(insert_at, NightStep::Ravenkeeper { seat });
}
