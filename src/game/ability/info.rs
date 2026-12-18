//! Night info ability resolution (§9.6) + false info when disabled (§11.1).

use rand::seq::{IteratorRandom, SliceRandom};
use rand::Rng;

use crate::comms::PrivateMessage;
use crate::error::GameError;
use crate::game::ids::SeatId;
use crate::game::night::NightActionPayload;
use crate::game::phase::NightStep;
use crate::game::state::Game;
use crate::game::Seat;
use crate::roles::{
    all_demons, all_minions, all_outsiders, all_townsfolk, Character, CharacterType,
};

use super::register::{register_demon_for_ft, register_evil};
use super::NightEffect;

/// Resolve an info / passive-choice night step. Mutates game (private msgs, butler master).
pub fn resolve(
    game: &mut Game,
    step: NightStep,
    payload: Option<&NightActionPayload>,
) -> Result<NightEffect, GameError> {
    match step {
        NightStep::Spy { seat } => resolve_spy(game, seat),
        NightStep::Washerwoman { seat } => resolve_washerwoman(game, seat),
        NightStep::Librarian { seat } => resolve_librarian(game, seat),
        NightStep::Investigator { seat } => resolve_investigator(game, seat),
        NightStep::Chef { seat } => resolve_chef(game, seat),
        NightStep::Empath { seat } => resolve_empath(game, seat),
        NightStep::FortuneTeller { seat } => {
            let payload = payload.ok_or(GameError::WrongPayload)?;
            resolve_fortune_teller(game, seat, payload)
        }
        NightStep::Butler { seat } => {
            let payload = payload.ok_or(GameError::WrongPayload)?;
            resolve_butler(game, seat, payload)
        }
        NightStep::Undertaker { seat } => resolve_undertaker(game, seat),
        NightStep::Ravenkeeper { seat } => {
            let payload = payload.ok_or(GameError::WrongPayload)?;
            resolve_ravenkeeper(game, seat, payload)
        }
        _ => Ok(NightEffect::default()),
    }
}

fn stream_label(game: &Game, role: &str) -> String {
    format!("{role}:c{}", game.night_cursor)
}

fn seat_disabled(game: &Game, seat: SeatId) -> bool {
    game.seats
        .iter()
        .find(|s| s.id == seat)
        .map(|s| s.ability_disabled())
        .unwrap_or(true)
}

fn push_result(game: &mut Game, seat: SeatId, text: String) -> NightEffect {
    let msg = PrivateMessage::NightResult { text: text.clone() };
    game.private_inboxes.push(seat, msg.clone());
    NightEffect {
        private: vec![(seat, msg)],
    }
}

fn seat_name(game: &Game, seat: SeatId) -> String {
    game.seats
        .iter()
        .find(|s| s.id == seat)
        .map(|s| s.display_name.clone())
        .unwrap_or_else(|| format!("seat {}", seat.0))
}

fn format_seat(game: &Game, seat: SeatId) -> String {
    format!("{} (seat {})", seat_name(game, seat), seat.0)
}

// ---------------------------------------------------------------------------
// Pair-info helpers (Washerwoman / Librarian / Investigator)
// ---------------------------------------------------------------------------

struct PairInfo {
    character: Character,
    seat_a: SeatId,
    seat_b: SeatId,
}

fn pair_message(game: &Game, ability: &str, info: &PairInfo) -> String {
    format!(
        "{ability}: one of {} and {} is the {}.",
        format_seat(game, info.seat_a),
        format_seat(game, info.seat_b),
        info.character.display_name()
    )
}

fn seats_of_type(game: &Game, ty: CharacterType) -> Vec<(SeatId, Character)> {
    game.seats
        .iter()
        .filter_map(|s| {
            let c = s.true_character?;
            if c.character_type() == ty {
                Some((s.id, c))
            } else {
                None
            }
        })
        .collect()
}

/// Owners eligible for WW/Lib/Inv "correct" seat.
///
/// True seats of `ty`, plus Spy/Recluse registration via [`super::register`]:
/// - Spy may register as Townsfolk or Outsider
/// - Recluse may register as Minion (or Demon for Demon-typed detections)
///
/// The `acting_seat` (info role) is never included as an owner — they do not learn
/// about themselves as the pair's "correct" seat.
fn pair_owners(
    game: &Game,
    ty: CharacterType,
    stream: &str,
    acting_seat: SeatId,
    rng: &mut impl Rng,
) -> Vec<(SeatId, Character)> {
    use super::register::{register_as_type_owner_with, TypeOwnerOpts};

    let opts = TypeOwnerOpts {
        acting_seat: Some(acting_seat),
    };
    let mut owners: Vec<(SeatId, Character)> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for s in &game.seats {
        if s.id == acting_seat {
            continue;
        }
        let lab = format!("{stream}:owner:{}", s.id.0);
        if let Some(character) = register_as_type_owner_with(game, s.id, ty, &lab, opts) {
            if seen.insert(s.id) {
                owners.push((s.id, character));
            }
        }
    }
    // Keep a stable random order for pick (caller may index randomly).
    owners.shuffle(rng);
    owners
}

fn pair_info_from_owners(
    game: &Game,
    owners: &[(SeatId, Character)],
    acting_seat: SeatId,
    rng: &mut impl Rng,
) -> Option<PairInfo> {
    if owners.is_empty() {
        return None;
    }
    let (correct_seat, character) = owners[rng.gen_range(0..owners.len())];
    // Decoy pool: everyone except correct owner and the acting info seat.
    // Exception: when correct is the acting seat (sole-TF WW), decoys are any other seats.
    let others: Vec<SeatId> = game
        .seats
        .iter()
        .map(|s| s.id)
        .filter(|id| {
            if *id == correct_seat {
                return false;
            }
            if correct_seat != acting_seat && *id == acting_seat {
                return false;
            }
            true
        })
        .collect();
    if others.is_empty() {
        return None;
    }
    let wrong = others[rng.gen_range(0..others.len())];
    let (seat_a, seat_b) = if rng.gen_bool(0.5) {
        (correct_seat, wrong)
    } else {
        (wrong, correct_seat)
    };
    Some(PairInfo {
        character,
        seat_a,
        seat_b,
    })
}

fn truthful_pair_info(
    game: &Game,
    ty: CharacterType,
    pool: &[Character],
    stream: &str,
    acting_seat: SeatId,
    rng: &mut impl Rng,
) -> Option<PairInfo> {
    let _ = pool;
    let owners = pair_owners(game, ty, stream, acting_seat, rng);
    pair_info_from_owners(game, &owners, acting_seat, rng)
}

/// When the only true owner of `ty` is the acting seat itself (sole TF Washerwoman),
/// include them so the pair still names a real in-play character of that type.
fn sole_actor_pair_info(
    game: &Game,
    ty: CharacterType,
    acting_seat: SeatId,
    rng: &mut impl Rng,
) -> Option<PairInfo> {
    let true_of_ty: Vec<(SeatId, Character)> = seats_of_type(game, ty);
    if true_of_ty.len() != 1 {
        return None;
    }
    let (only_seat, character) = true_of_ty[0];
    if only_seat != acting_seat {
        return None;
    }
    pair_info_from_owners(game, &[(acting_seat, character)], acting_seat, rng)
}

fn lie_pair_info(
    game: &Game,
    pool: &[Character],
    acting_seat: SeatId,
    rng: &mut impl Rng,
) -> Option<PairInfo> {
    let ids: Vec<SeatId> = game
        .seats
        .iter()
        .map(|s| s.id)
        .filter(|id| *id != acting_seat)
        .collect();
    if ids.len() < 2 {
        return None;
    }
    let mut pick = ids;
    pick.shuffle(rng);
    let character = *pool.choose(rng)?;
    Some(PairInfo {
        character,
        seat_a: pick[0],
        seat_b: pick[1],
    })
}

fn resolve_pair_role(
    game: &mut Game,
    seat: SeatId,
    ability: &str,
    ty: CharacterType,
    pool: &[Character],
    stream: &str,
    zero_message: Option<&str>,
) -> Result<NightEffect, GameError> {
    let label = stream_label(game, stream);
    let mut rng = game.rng.substream(&label);
    let disabled = seat_disabled(game, seat);

    if disabled {
        if let Some(text) = game.take_host_lie() {
            return Ok(push_result(game, seat, text));
        }
    }

    if !disabled {
        // 1. Truthful pair via registration-aware owners (excludes acting seat).
        //    Sole minion/outsider cannot hide (register sole-hide rule) so Investigator
        //    always has a true owner when a minion is in play — no force-true fallback.
        if let Some(info) = truthful_pair_info(game, ty, pool, stream, seat, &mut rng) {
            let text = pair_message(game, ability, &info);
            return Ok(push_result(game, seat, text));
        }
        // 2. Owners empty after registration (zero registering outsiders/minions of the
        //    requested type — sole Recluse/Spy cannot hide from Lib/Inv):
        //    optional "0 of type" zero_message.
        if let Some(z) = zero_message {
            return Ok(push_result(game, seat, z.to_string()));
        }
        // 3. Washerwoman sole TF: acting seat is the only true TF — include them as owner.
        if ty == CharacterType::Townsfolk {
            if let Some(info) = sole_actor_pair_info(game, ty, seat, &mut rng) {
                let text = pair_message(game, ability, &info);
                return Ok(push_result(game, seat, text));
            }
        }
    }

    // Disabled, or no owners and no zero path: lie (host queue already tried above).
    let info = lie_pair_info(game, pool, seat, &mut rng)
        .ok_or(GameError::IllegalAction("cannot generate pair info"))?;
    let text = pair_message(game, ability, &info);
    Ok(push_result(game, seat, text))
}

// ---------------------------------------------------------------------------
// Spy grimoire
// ---------------------------------------------------------------------------

/// Structured grimoire snapshot for the Spy (true if ability active; seeded fake if disabled).
fn resolve_spy(game: &mut Game, seat: SeatId) -> Result<NightEffect, GameError> {
    let disabled = seat_disabled(game, seat);
    if disabled {
        if let Some(text) = game.take_host_lie() {
            return Ok(push_result(game, seat, text));
        }
    }
    let text = if disabled {
        let label = stream_label(game, "spy_lie");
        let mut rng = game.rng.substream(&label);
        format_fake_grimoire(game, seat, &mut rng)?
    } else {
        format_true_grimoire(game)
    };
    Ok(push_result(game, seat, text))
}

fn format_true_grimoire(game: &Game) -> String {
    format_grimoire(
        &game.seats,
        game.red_herring,
        &game.deaths_tonight,
        game.executed_today,
    )
}

fn format_fake_grimoire(game: &Game, spy: SeatId, rng: &mut impl Rng) -> Result<String, GameError> {
    // Deal a separate fictional bag. Never copy reminder flags from real seats.
    let seed = crate::rng::SeededRng::from_seed(rng.gen());
    let bag = crate::game::setup::build_bag(&seed, game.seats.len() as u8)?;
    let mut seats: Vec<_> = game
        .seats
        .iter()
        .zip(bag.assignments)
        .map(|(real, role)| {
            let mut s = Seat::new(real.id, &real.display_name);
            s.alive = real.alive;
            s.true_character = Some(role.true_character);
            s.believed_character = role.believed_character;
            s
        })
        .collect();

    // Keep the viewer's own token plausible. Move the displaced token and its
    // red herring together when swapping the fictional Minion into that seat.
    let minion = seats
        .iter()
        .position(|s| s.true_character == Some(Character::Spy))
        .or_else(|| {
            seats.iter().position(|s| {
                s.true_character
                    .is_some_and(|c| c.character_type() == CharacterType::Minion)
            })
        })
        .ok_or(GameError::IllegalAction("missing Minion in Spy bag"))?;
    let viewer = spy.0 as usize;
    seats[minion].true_character = seats[viewer].true_character;
    seats[minion].believed_character = seats[viewer].believed_character;
    seats[viewer].true_character = Some(Character::Spy);
    seats[viewer].believed_character = None;
    let red = bag
        .red_herring
        .map(|id| if id == spy { seats[minion].id } else { id });
    if seats
        .iter()
        .any(|s| s.alive && s.true_character == Some(Character::Poisoner))
    {
        if let Some(target) = seats.iter_mut().filter(|s| s.id != spy).choose(rng) {
            target.poisoned = true;
        }
    }
    if matches!(game.phase, crate::game::Phase::Night { .. }) {
        if let Some(monk) = seats
            .iter()
            .find(|s| s.alive && s.true_character == Some(Character::Monk))
            .map(|s| s.id)
        {
            if let Some(target) = seats
                .iter_mut()
                .filter(|s| s.id != monk && s.alive)
                .choose(rng)
            {
                target.monk_protected_tonight = true;
            }
        }
    }
    Ok(format_grimoire(&seats, red, &[], None))
}

fn format_grimoire(
    seats: &[Seat],
    red: Option<SeatId>,
    deaths: &[SeatId],
    executed: Option<SeatId>,
) -> String {
    let mut lines = vec!["Spy: Grimoire".to_string()];
    for s in seats {
        let name = s
            .true_character
            .map(|c| c.display_name())
            .unwrap_or("unknown");
        let life = if s.alive { "alive" } else { "dead" };
        let mut line = format!(
            "- {} (seat {}): {life}, {name}, poisoned={}",
            s.display_name, s.id.0, s.poisoned
        );
        if let Some(face) = s.believed_character {
            line.push_str(&format!(", believed={}", face.display_name()));
        }
        if let Some(master) = s.butler_master {
            line.push_str(&format!(", butler_master={}", master.0));
        }
        for (active, marker) in [
            (red == Some(s.id), "red_herring"),
            (s.monk_protected_tonight, "monk_protected_tonight"),
            (s.slayer_used, "slayer_used"),
            (s.virgin_ability_used, "virgin_ability_used"),
            (deaths.contains(&s.id), "died_tonight"),
            (executed == Some(s.id), "executed_today"),
        ] {
            if active {
                line.push_str(&format!(", {marker}=true"));
            }
        }
        lines.push(line);
    }
    lines.join("\n")
}

fn resolve_washerwoman(game: &mut Game, seat: SeatId) -> Result<NightEffect, GameError> {
    resolve_pair_role(
        game,
        seat,
        "Washerwoman",
        CharacterType::Townsfolk,
        all_townsfolk(),
        "washerwoman",
        None,
    )
}

fn resolve_librarian(game: &mut Game, seat: SeatId) -> Result<NightEffect, GameError> {
    resolve_pair_role(
        game,
        seat,
        "Librarian",
        CharacterType::Outsider,
        all_outsiders(),
        "librarian",
        Some("Librarian: there are 0 Outsiders in play."),
    )
}

fn resolve_investigator(game: &mut Game, seat: SeatId) -> Result<NightEffect, GameError> {
    resolve_pair_role(
        game,
        seat,
        "Investigator",
        CharacterType::Minion,
        all_minions(),
        "investigator",
        None,
    )
}

// ---------------------------------------------------------------------------
// Chef / Empath
// ---------------------------------------------------------------------------

fn chef_true_count(game: &Game) -> u8 {
    let n = game.seats.len();
    if n < 2 {
        return 0;
    }
    // Single registration per seat for this whole Chef detection.
    // Evil–Recluse–Evil can only be 0 or 2, never a middle "1" from re-rolling the Recluse.
    let evil: Vec<bool> = game
        .seats
        .iter()
        .map(|s| {
            let lab = format!("chef_reg:{}:{}", game.night_cursor, s.id.0);
            register_evil(game, s.id, &lab)
        })
        .collect();
    let mut count = 0u8;
    for i in 0..n {
        if evil[i] && evil[(i + 1) % n] {
            count += 1;
        }
    }
    count
}

fn resolve_chef(game: &mut Game, seat: SeatId) -> Result<NightEffect, GameError> {
    if seat_disabled(game, seat) {
        if let Some(text) = game.take_host_lie() {
            return Ok(push_result(game, seat, text));
        }
    }
    let truth = chef_true_count(game);
    let shown = if seat_disabled(game, seat) {
        let label = stream_label(game, "chef_lie");
        let mut rng = game.rng.substream(&label);
        lie_chef_count(&mut rng, truth, game.seats.len())
    } else {
        truth
    };
    let text = format!("Chef: you learn that there are {shown} pairs of evil neighbors.");
    Ok(push_result(game, seat, text))
}

fn lie_chef_count(rng: &mut impl Rng, truth: u8, n: usize) -> u8 {
    let max = 4u8.min(n as u8);
    let options: Vec<u8> = (0..=max).filter(|&x| x != truth).collect();
    if options.is_empty() {
        truth
    } else {
        options[rng.gen_range(0..options.len())]
    }
}

/// Living neighbors CW / CCW (skip dead). Same seat counted once if only one other living.
pub fn empath_true_count(game: &Game, seat: SeatId) -> u8 {
    let Some(idx) = game.seats.iter().position(|s| s.id == seat) else {
        return 0;
    };
    let Some(cw) = next_living_index(&game.seats, idx, 1) else {
        return 0;
    };
    let Some(ccw) = next_living_index(&game.seats, idx, -1) else {
        return 0;
    };
    // Alone: both walks return self.
    if cw == idx {
        return 0;
    }
    if cw == ccw {
        let id = game.seats[cw].id;
        let lab = format!("empath_reg:{}:{}", game.night_cursor, id.0);
        return if register_evil(game, id, &lab) { 1 } else { 0 };
    }
    let mut count = 0u8;
    for ni in [cw, ccw] {
        let id = game.seats[ni].id;
        let lab = format!("empath_reg:{}:{}", game.night_cursor, id.0);
        if register_evil(game, id, &lab) {
            count += 1;
        }
    }
    count
}

fn next_living_index(seats: &[crate::game::seat::Seat], from: usize, dir: isize) -> Option<usize> {
    let n = seats.len() as isize;
    if n == 0 {
        return None;
    }
    for step in 1..=n {
        let i = (from as isize + dir * step).rem_euclid(n) as usize;
        if seats[i].alive {
            return Some(i);
        }
    }
    None
}

fn lie_count_0_2(rng: &mut impl Rng, truth: u8) -> u8 {
    let options: Vec<u8> = (0u8..=2).filter(|&x| x != truth).collect();
    options[rng.gen_range(0..options.len())]
}

fn resolve_empath(game: &mut Game, seat: SeatId) -> Result<NightEffect, GameError> {
    if seat_disabled(game, seat) {
        if let Some(text) = game.take_host_lie() {
            return Ok(push_result(game, seat, text));
        }
    }
    let truth = empath_true_count(game, seat);
    let shown = if seat_disabled(game, seat) {
        let label = stream_label(game, "empath_lie");
        let mut rng = game.rng.substream(&label);
        lie_count_0_2(&mut rng, truth)
    } else {
        truth
    };
    let text = format!("Empath: you learn that {shown} of your living neighbors are evil.");
    Ok(push_result(game, seat, text))
}

// ---------------------------------------------------------------------------
// Fortune Teller
// ---------------------------------------------------------------------------

fn ft_true_yes(game: &Game, a: SeatId, b: SeatId) -> bool {
    for (seat, tag) in [(a, "a"), (b, "b")] {
        if game.red_herring == Some(seat) {
            return true;
        }
        let lab = format!("ft_reg:{}:{}:{}", game.night_cursor, seat.0, tag);
        if register_demon_for_ft(game, seat, &lab) {
            return true;
        }
    }
    false
}

fn resolve_fortune_teller(
    game: &mut Game,
    seat: SeatId,
    payload: &NightActionPayload,
) -> Result<NightEffect, GameError> {
    let NightActionPayload::PickTwo { a, b } = payload else {
        return Err(GameError::WrongPayload);
    };
    if seat_disabled(game, seat) {
        if let Some(text) = game.take_host_lie() {
            return Ok(push_result(game, seat, text));
        }
    }
    let truth = ft_true_yes(game, *a, *b);
    let shown = if seat_disabled(game, seat) {
        // §11.1: always lie when disabled.
        !truth
    } else {
        truth
    };
    let answer = if shown { "yes" } else { "no" };
    let text = format!(
        "Fortune Teller: {} — at least one of {} and {} is a Demon? {answer}.",
        if shown { "YES" } else { "NO" },
        format_seat(game, *a),
        format_seat(game, *b),
    );
    Ok(push_result(game, seat, text))
}

// ---------------------------------------------------------------------------
// Butler / Undertaker / Ravenkeeper
// ---------------------------------------------------------------------------

fn resolve_butler(
    game: &mut Game,
    seat: SeatId,
    payload: &NightActionPayload,
) -> Result<NightEffect, GameError> {
    let NightActionPayload::PickOne { target } = payload else {
        return Err(GameError::WrongPayload);
    };
    // Always store master; day vote enforces ability_disabled (no real restriction).
    if let Some(s) = game.seats.iter_mut().find(|s| s.id == seat) {
        s.butler_master = Some(*target);
    }
    let text = format!("Butler: your master is {}.", format_seat(game, *target));
    Ok(push_result(game, seat, text))
}

fn resolve_undertaker(game: &mut Game, seat: SeatId) -> Result<NightEffect, GameError> {
    use super::register::register_character;

    if seat_disabled(game, seat) {
        if let Some(text) = game.take_host_lie() {
            return Ok(push_result(game, seat, text));
        }
    }
    let executed = game.executed_today;
    let shown = if seat_disabled(game, seat) {
        let label = stream_label(game, "undertaker_lie");
        let mut rng = game.rng.substream(&label);
        random_pool_character(&mut rng)
    } else if let Some(ex) = executed {
        let lab = format!("undertaker_reg:{}:{}", game.night_cursor, ex.0);
        register_character(game, ex, &lab, Some(seat)).unwrap_or(Character::Imp)
    } else {
        // Should not wake without execution; soft fallback.
        return Ok(push_result(
            game,
            seat,
            "Undertaker: nobody was executed today.".into(),
        ));
    };
    let text = format!(
        "Undertaker: the player executed today was the {}.",
        shown.display_name()
    );
    Ok(push_result(game, seat, text))
}

fn resolve_ravenkeeper(
    game: &mut Game,
    seat: SeatId,
    payload: &NightActionPayload,
) -> Result<NightEffect, GameError> {
    use super::register::register_character;

    let NightActionPayload::PickOne { target } = payload else {
        return Err(GameError::WrongPayload);
    };
    let shown = if seat_disabled(game, seat) {
        let queued = game.take_host_lie();
        if *target == seat && game.seats[seat.0 as usize].is_drunk_outsider {
            // Preserve the Townsfolk face even on a self-read with a queued lie.
            Character::Ravenkeeper
        } else if let Some(text) = queued {
            return Ok(push_result(game, seat, text));
        } else {
            let label = stream_label(game, "ravenkeeper_lie");
            let mut rng = game.rng.substream(&label);
            random_pool_character(&mut rng)
        }
    } else {
        // Spy/Recluse may misregister; exclude viewer's face from misreg tokens.
        let lab = format!("ravenkeeper_reg:{}:{}", game.night_cursor, target.0);
        register_character(game, *target, &lab, Some(seat)).unwrap_or(Character::Soldier)
    };
    let text = format!(
        "Ravenkeeper: {} is the {}.",
        format_seat(game, *target),
        shown.display_name()
    );
    Ok(push_result(game, seat, text))
}

fn random_pool_character(rng: &mut impl Rng) -> Character {
    let pool: Vec<Character> = all_townsfolk()
        .iter()
        .chain(all_outsiders().iter())
        .chain(all_minions().iter())
        .chain(all_demons().iter())
        .copied()
        .collect();
    *pool.choose(rng).unwrap_or(&Character::Soldier)
}

#[cfg(test)]
mod unit_tests {
    use super::*;
    use crate::game::{RoleAssignment, StartOpts};

    fn five(
        a0: Character,
        a1: Character,
        a2: Character,
        a3: Character,
        a4: Character,
        seed: u64,
    ) -> Game {
        let lobby = Game::create(
            vec!["A".into(), "B".into(), "C".into(), "D".into(), "E".into()],
            seed,
        )
        .unwrap();
        let host = lobby.host_token.clone();
        let mut g = lobby.game;
        g.start_game(
            &host,
            StartOpts {
                assignments: Some(vec![
                    RoleAssignment::normal(SeatId(0), a0),
                    RoleAssignment::normal(SeatId(1), a1),
                    RoleAssignment::normal(SeatId(2), a2),
                    RoleAssignment::normal(SeatId(3), a3),
                    RoleAssignment::normal(SeatId(4), a4),
                ]),
                ..Default::default()
            },
        )
        .unwrap();
        g
    }

    #[test]
    fn spy_reminders_are_real_only_in_the_healthy_result() {
        use Character::*;
        let mut g = five(Spy, Imp, Slayer, Virgin, Butler, 28);
        let fake = |game: &Game| {
            let mut rng = game.rng.substream("test_spy");
            format_fake_grimoire(game, SeatId(0), &mut rng).unwrap()
        };
        let baseline = fake(&g);
        g.red_herring = Some(SeatId(1));
        g.seats[1].monk_protected_tonight = true;
        g.seats[2].slayer_used = true;
        g.seats[3].virgin_ability_used = true;
        g.seats[4].butler_master = Some(SeatId(3));
        g.seats[4].poisoned = true;
        let real = format_true_grimoire(&g);
        for marker in [
            "red_herring=true",
            "monk_protected_tonight=true",
            "slayer_used=true",
            "virgin_ability_used=true",
            "butler_master=3",
            "poisoned=true",
        ] {
            assert!(real.contains(marker), "{marker} missing from {real}");
        }
        g.seats[0].poisoned = true;
        assert_eq!(baseline, fake(&g));
        let result = resolve_spy(&mut g, SeatId(0)).unwrap();
        let [(SeatId(0), PrivateMessage::NightResult { text })] = result.private.as_slice() else {
            panic!("expected a Spy-only result");
        };
        assert!(text.lines().nth(1).unwrap().contains("Spy, poisoned=false"));
    }

    #[test]
    fn empath_neighbors_count_unit() {
        // A Soldier, B Imp, C Empath, D Soldier, E Soldier — Empath neighbors Imp + Soldier => 1
        let g = five(
            Character::Soldier,
            Character::Imp,
            Character::Empath,
            Character::Soldier,
            Character::Chef,
            11,
        );
        assert_eq!(empath_true_count(&g, SeatId(2)), 1);
    }
}
